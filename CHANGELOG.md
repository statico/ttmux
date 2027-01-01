# Changelog

## 1.5.1 — 2027-01-01

- The window title of your terminal follows the focused pane. Before, it stayed
  at the command that started ttmux, and Ghostty showed that command on every
  desktop notification.

## 1.5.0 — 2026-12-25

- A terminal that stops reading for a few seconds stays attached, and gets
  one repaint when it reads again. Before, the server closed the connection
  after 2 seconds, and the client quit with `truncated frame`.
- The session log says when the server drops a client, and why.
- A window command with no `-t` acts on the window that the script runs in, as
  pane commands already did. Before, `ttmux kill-window` in a script killed the
  window you were looking at. This applies to `rename-window`, `swap-window`,
  `move-window` and `list-panes` too.
- Ctrl+\, Ctrl+], Ctrl+^ and Ctrl+_ reach the pane in a terminal without the
  kitty keyboard protocol. Before, they selected tabs 4 to 7.
- Flags after `--` belong to the command being run, as API.md says.
  `ttmux split-window -- top -d 5` no longer loses the `-d`.
- `last-window` goes back from a window you just opened.
- `send-keys` knows the tmux key names `BSpace`, `BTab`, `DC`, `IC`, `NPage` and
  `PPage`, and stacked modifiers such as `C-M-x`. Before, it typed them out.
- `set-option` leaves a config file that it cannot read alone, and says so.
  Before, it wrote the defaults over it.
- A key or click whose action fails shows a note. Before, it ended the session:
  a split was enough if the shell in the config did not exist.
- A server that ran out of open files accepts new clients again later. Before,
  it stopped listening for good.
- Rows with wide characters are no longer garbled when a client attaches or
  catches up.
- Several `ttmux` commands started at the same moment share one server. Before,
  they could leave behind a server that nothing could reach.
- A split made while `ttmux connect` is reconnecting no longer breaks the
  connection.
- A client that attaches gets the cursor shape that the program asked for.
- Making a pane narrower through the middle of a wide character no longer
  crashes the server when that line is next edited.
- A large paste into a program that is not reading its input no longer freezes
  every pane.
- Making a pane shorter keeps the newest lines and the prompt on screen. The
  oldest go to scrollback. Before, the newest were deleted.
- Ctrl+C in the middle of a kitty image no longer hides the prompt.
- A window title with a `;` in it is no longer ignored.
- After `ttmux upgrade`, closing a pane stops its background jobs, as it did
  before the upgrade.
- A wide character in the last column of the command line no longer crashes the
  server.
- The command palette and `choose-pane` no longer crash the server when the
  terminal is one row high.
- A paste goes to the command line, prompt or list that is open. Before, it was
  typed into the pane underneath, where a newline would run it.
- When the tabs do not fit in the middle of the status bar, they scroll to show
  the active one. Before, all of them disappeared.
- A selection that starts on the right half of a wide character copies that
  character.
- The rename-tab prompt names the tab it was opened for, even if another tab is
  in view when you press Enter.
- `choose-pane` goes to the pane you picked, even if a tab closed while the list
  was open.
- `ttmux connect` shows every pane of a remote tab, as long as any pane here has
  room. Before, panes that did not fit beside the focused one were lost.
- A name that you give to a remote tab here stays when something changes on the
  remote host.
- Swapping a zoomed pane keeps that pane zoomed. Before, the screen showed the
  other pane while your typing went to the first.
- `last-window` also goes back after `break-pane`, `join-pane`, `next-alert`, and
  a pane dropped on the status bar.
- With `appearance.gap` set, you can grab a pane by its title and a floating pane
  by its corner again.
- **Security:** a file name can no longer run a command when you open the file
  from a pane. This needed quotes around the `{}` in `[open.commands]`, as in
  `vim "{}"`. The built-in commands were not affected.
- Settings: a new key for a binding with a prefix keeps the prefix. Before,
  `ctrl+t z` changed to `x` took plain `x` away from your shell.
- Settings: <kbd>d</kbd> does nothing while you are in the list of sections.
  Before, it unbound a key or deleted a command that was not highlighted.
- Settings: you can change a binding that the config spells another way, such as
  `option+f9` for `alt+f9`.
- Settings: Enter on a list that you did not edit no longer splits an item at
  its comma.
- Settings: the list of actions for a new key scrolls to the selected one.
- Settings: a number that you type is held to the range of its row.
- The copy mode cursor stays on screen when the pane gets narrower.
- A pane title with a joined emoji no longer runs over the border.
- A wide character beside a floating pane or a box no longer hides its edge.
- A click under an open list or prompt no longer changes the focused pane or reaches the program there.
- A floating pane that is docked while you drag it is let go.
- A divider you hold is let go when a pane opens, closes or floats, so the drag no longer moves another divider.
- A tab you hold is let go when another tab closes or moves, so the drag no longer moves the wrong tab.
- A split that has no room leaves a zoomed pane zoomed.
- `list-panes` lists the panes that a zoom hides.
- With `focus-follows-mouse`, a program that asks for pointer movement gets it.
- With no title row, a click on the first row of a tiled pane reaches the program.
- A pane you were dragging when you changed tabs is no longer held when you come back.
- `last-pane` works after a pane joins a tab.
- A kitty image that is sent first and placed after is drawn. Before, the pane
  stayed blank.
- An animated kitty image shows its first frame. Before, it showed nothing.
- A program that asks for the cursor position at the end of a full line gets the
  last column, not the one after it.
- A new pane height no longer breaks wrapped lines in two or overwrites the last
  character of a full line.
- Inserting or deleting lines outside the scroll region no longer moves the lines
  inside it.
- An escape sequence with a huge count no longer stalls the session or adds blank
  lines to the scrollback.
- An escape sequence (OSC) that never ends no longer uses memory without limit. One
  over 16 MB, such as a very large clipboard copy, is dropped.
- Keys that you type while a client attaches reach the pane. Arrow keys and pastes
  in that half second are still lost.
- A key binding on `shift+tab` or `backtab` works.
- A client that the server turns away says why, such as a protocol mismatch, and
  not "server did not say hello".
- `capture-pane -S -N` gives N lines of history also when the bottom of the screen
  is blank.
- `set-option` takes a number for an option that is text, such as the color `42`.
- A command whose output goes to a program that stops early, such as
  `ttmux ls | head -1`, no longer panics.
- A session ends at once when one of its clients is on a slow link.
- A window that you resize while a client attaches is filled.
- `ttmux ls` lists a session with `.new.` in its name, and `ttmux upgrade` works
  with a session name that is almost too long.
- A client that fell behind gets the right cursor shape when it catches up.
- Commands that you start at the same time no longer fail with "File exists" when
  the socket directory is new.
- The server no longer keeps a finished thread for each client that ever attached.
- F13 to F20 reach the program in the pane, and `send-keys S-Tab` sends shift+tab.
- `list-panes -F` knows `#{window_name}` and `#{window_active}`.
- The `set-option` example in the help uses the real option name.
- Double-click the title of a pane, or a tab in the status bar, to rename it.
- `ttmux join-pane` with no `-t` in a script joins the window that the script runs
  in, not the one you are looking at.
- Text beside a box that covers the first half of a wide character no longer moves
  one column to the left.
- Copying from a pane that you scrolled back and then made shorter copies the
  lines that it shows.
- A program that sets a scroll region and prints without moving the cursor starts
  on the first row of the screen, as in tmux and xterm.
- `-h` or `--help` inside a value no longer prints help in place of running the
  command: `ttmux new-window df -h`, or `ttmux set-option KEY command split-window -h`.
- `split-window`, `new-window` and `respawn-pane` leave the words after the command
  to it, as tmux does. Before, `new-window tail -n 5 log` ran `tail log` in a window
  named 5. Give ttmux's own flags before the command.
- A command that you send to another session from a pane acts on the focused pane
  there, not on the pane that has the same number as yours.
- `send-keys` types a word that ends in `+`, such as `1+`, whole.
- `send-keys` keeps the spaces around a one-character word or a key name.
- `send-keys` types words such as `F0` and `f42`, which are not keys.
- `-t` finds a window whose name is a number, such as `404`.
- `#{window_width}` and `#{window_id}` in `list-panes -F` no longer print the
  width and id of the pane.
- A `split-window` that fails because there is no room no longer changes the window
  you are looking at.
- `last-w`, `next-w`, `previous-w` and `move-p` work as short forms.
- Three recipes in `API.md` now do what they say when you run them in a pane.
- In copy mode, the cursor stays in view when you scroll with the wheel or a
  scroll key.
- The prefix and `r` reload the config in the tmux and screen presets too.
- Option-click opens a file with wide or combining characters in its name, such as
  `日本.md`.
- The first pane of a new session starts in the directory where you ran `ttmux`,
  as in tmux, and not in your home directory.
- Messages show with the default status bar. Before, the text of `display-message`
  and errors from the `:` line showed only if you had added the `message` widget.
- `ttmux kill-session --help`, and `--help` with the other session commands, prints
  help. Before, it ran the command.
- Turning `general.mouse` on or off reaches the terminals that are attached.
- If the config file has an error when a session starts, ttmux shows the error.
  Before, it used the defaults and said nothing.
- ttmux shows the first line of `[keys]` that it cannot use, at the start and when
  you reload the config.
- `ttmux kill-server -t NAME` is an error. Before, it ignored the name and ended
  every session.
- Boxes that programs draw with the line drawing characters of a terminal, such as
  those of Python's curses, show as lines and not as letters like `lqqk`.
- A byte that is not UTF-8, as in a Latin-1 file, shows as `�`. Before, it was
  dropped and the rest of the line moved left.
- Blank lines that scrolling, inserting or deleting opens have the current
  background colour. Before, vim with a coloured background left stripes.
- Programs that repeat a character with `CSI b`, as newer versions of ncurses do
  for long lines, draw all of it and not one character.
- Programs can turn off line wrapping (`tput rmam`).
- `CSI s` and `CSI u` save and restore the cursor.
- Programs can set and clear tab stops, as `tabs -4` does.
- In terminals with the kitty keyboard protocol, alt and shift with a symbol or
  letter reach the program as the shifted character, such as `M->` in emacs.
- In the same terminals, ctrl+^, ctrl+_ and ctrl+@ reach the program. Before, it
  got a plain `6`, `-` or `2`.
- Copying a wrapped line of wide characters no longer adds a newline where one
  column was left at the margin.
- An emoji such as ⚠️ or a flag in the last column goes to the next line whole.
- Inserting text in the middle of a wide character no longer leaves half of it.
- Long lines that wrapped stay one line after `ttmux upgrade`, so copying one
  from the history adds no newlines.
- Long lines wrap again when a pane changes width, in the history too, as in
  tmux and Ghostty. Before, a narrower pane cut them for good. A view that is
  scrolled back and a copy-mode selection stay on their text.
- `general.rewrap-prompt` sets what happens to the shell prompt then. Off, the
  default, it is left for the shell to draw again, as in Ghostty. On, it wraps
  like other text, as in tmux, which can leave bits of old prompts on screen.

## 1.4.1 — 2026-12-23

- Drag a pane by its title onto a tab in the status bar to move it into that
  tab. Drop it between two tabs, where a `|` shows, or past the last one, to
  give it a new tab there.
- A drag that ends over the status bar now ends. Before, the bar ignored the
  release, so a pane, a divider or a copy-mode selection stayed held until
  the next click.

## 1.4.0 — 2026-12-08

- Option-click a file path in a pane to open the file in a new pane beside
  it (#11). `[open.commands]` gives a command for each list of extensions, for
  example `glow` for `.md`, and `default` (`less`) opens everything else.
  `open.placement` sets where the pane opens: beside the pane along its longer
  side, in a fixed direction, or floating. The next file from the same pane
  opens in the same new pane. In a `connect` pane, the far host opens the
  file with its own settings. You can set all of it in the Open section of
  the settings screen. `ttmux open-file PATH` does the same from a
  script. Thanks @cromedome for the idea and the design.
- A new pane or tab starts its program at the size it shows at. Before, the
  program started at 80×24 and got the real size a moment later. A program
  that lays out its text only once, like `glow`, kept the wrong width.
- A pane that runs a command adds `-+F` to `$LESS`. Before, a `-F` there
  made `less`, and `glow -p` with it, quit on a short file and close the
  pane at once.
- The test suite runs its panes in `/bin/sh`, so `make check` passes with
  any login shell or prompt, such as powerlevel10k or fish (#12). Thanks
  @cromedome.

## 1.3.0 — 2026-12-02

- `ttmux upgrade` connects again to the hosts you were connected to (#10).
  Before, their tabs went away until you ran `connect`. The build you upgrade
  from needs this change too, so the first upgrade still drops them.
- The progress bar that Ghostty and other terminals draw (OSC 9;4) now shows
  only the active tab, and only while ttmux marks that tab busy. Before, any
  pane could turn it on. The new `general.progress-bar` setting turns it off.
- Each pane shows its own status in its border title: a spinner for busy, `●`
  for "needs you", and `✓` for done.
- A program that draws a progress bar makes its tab busy.
- The settings screen saves each change as you make it. It writes only the
  setting that changed, and keeps comments and hand edits in the file.
- In the settings screen, the left arrow always goes back to the sections.
  <kbd>Enter</kbd>, <kbd>-</kbd> and <kbd>+</kbd> change a value.
  <kbd>Esc</kbd> goes back one level, and closes the screen only from the
  sections. <kbd>Tab</kbd> and the up and down arrows keep the text you typed.
- A `connect` link that has worked no longer gives up (#10). Before, if the
  session on the far host stopped (for example for an upgrade) or ssh
  failed once, its tabs went away. Now they stay struck through and ttmux
  keeps trying.
- Connects, drops and retries go in the session log, with the time.
- New `general.debug` setting. Turn it on in the settings screen or with
  `ttmux set-option general.debug true` to log what ssh says and each list
  of windows a connected host sends.
- A tab no longer shows the busy spinner because of text a finished
  command left above the shell prompt, such as cargo's `Running` line.
- `set-option` can set an option that is not in the config file yet.

## 1.2.1 — 2026-12-01

- On Linux, `connect` could hang before the remote tabs appeared, and
  never show them. It now connects every time. The fix is in
  `ttmux proxy`, which runs on the remote host, so update ttmux there.

## 1.2.0 — 2026-12-01

- ttmux can now show the windows of a ttmux session on another host in
  your own session (#10). Press the prefix and <kbd>g</kbd>, then type
  the host name, or run `ttmux connect HOST`. The remote windows show
  as tabs next to your own. Keys, splits and closes go to the remote
  panes. If the connection drops, the tab names are struck through and
  ttmux reconnects on its own. `ttmux disconnect HOST` removes the tabs,
  and the panes keep running on the other host.

  The connection goes through ssh only. ttmux runs
  `ssh HOST ttmux proxy`, which talks to the session that is already
  running there. No port or socket is opened on either host. ssh must
  log in without a prompt, and both hosts need ttmux 1.2.0 or later.
  The remote session must be named `main`. See `connect` in API.md, and
  "Remote sessions" in SECURITY.md.
- The README now says why ttmux is called ttmux.

## 1.1.4 — 2026-11-17

- The detach key now detaches only the client that pressed it. Before,
  when more than one terminal was attached to the same session, a
  detach in one of them detached all of them. A `detach` sent as a
  script command still detaches every client.
- On macOS, closing a pane now also stops the jobs that its shell put
  in the background. Before, these jobs could keep running after the
  pane was gone.

## 1.1.3 — 2026-11-11

- In copy mode, a mouse drag that goes above or below the pane now
  scrolls the pane, as it does in tmux. The selection grows onto the
  lines that come into view. The pane keeps scrolling while you hold
  the button outside it, so you can select more than one screen of
  text. This needs `general.copy-mode = true`.

## 1.1.2 — 2026-10-30

- The cursor in a text field is now the character under it, shown in
  reverse colors. Before, the cursor was a thin bar that took a column
  of its own and moved the text after it to the right. With the cursor
  at the start, for example after <kbd>ctrl+a</kbd> in the rename
  prompt, the name looked like it had a space in front of it. Nothing
  was added to the name. This change applies to every text field: the
  rename prompt, the command palette, the pane switcher, the command
  line, the settings screen, and the color picker.

## 1.1.1 — 2026-10-29

- The `starfield` status bar effect twinkles now. Before, it put new
  stars in new places every second. Now each star stays in its cell and
  fades in and out slowly, on its own timing, so the bar looks calm.
  The idea comes from the starfield in the Codex CLI.

## 1.1.0 — 2026-10-29

New ways to move between tabs and panes.

- The prefix and a digit from 1 to 9 go to that tab, as `prefix N` does
  in tmux, and 0 goes to the tenth tab. This works in every keymap.
- <kbd>ctrl+1</kbd> to <kbd>ctrl+9</kbd> and <kbd>ctrl+0</kbd> go to a
  tab with no prefix. The new `general.tab-number-keys` setting, also on
  the settings screen, changes the modifier to `alt` or `ctrl-shift`, or
  turns the keys `off`. The ctrl keys need a terminal that has the kitty
  keyboard protocol. Other terminals send ctrl+1 as a plain `1`, and
  that still types `1`.
- <kbd>ctrl+{</kbd> and <kbd>ctrl+}</kbd> (ctrl+shift+[ and ]) go to the
  previous and next tab, as in a browser. They also need the kitty
  keyboard protocol.
- The help screen and the which-key popup show the ten tab keys as one
  row.
- <kbd>ctrl+'</kbd> opens a list of every tab and pane, with each pane's
  title and folder. Type to filter it, and press <kbd>Enter</kbd> to go to
  the tab or pane. The letters you type only need to come in order. The
  new `choose-pane` action is also on the prefix and <kbd>"</kbd> (Modern
  and screen keymaps) and the prefix and <kbd>w</kbd> or <kbd>s</kbd>
  (tmux keymap). In the Modern keymap, the prefix and <kbd>"</kbd> opened
  the command palette before; the prefix and <kbd>;</kbd> still does.
- The command palette uses the same matching, so `nt` finds `new-tab`.
  Its list now scrolls to keep the selected row on screen.
- As in tmux, a command can be shortened to the start of its name, if
  no other command starts the same way. `ttmux att` attaches, and
  `ttmux kill-ses -t work` ends a session. A start that fits more than
  one command, such as `kill-s`, is an error that lists them.
- Saving in the settings screen says so in the screen itself: "saved"
  and the path, or why the save failed. Before, the only sign was a
  message in the status bar, behind the settings screen.

## 1.0.1 — 2026-10-23

This release has the same code as 1.0.0.

- ttmux is on crates.io. Install it with `cargo install ttmux`. The
  vt100 fork that ttmux uses is published as the `ttmux-vt100` crate.
- The README is rewritten in plain English, and its install steps give
  `cargo install ttmux`.

## 1.0.0 — 2026-10-23

ttmux is out of beta. This release has the same code as 0.10.1.

- The README and `SECURITY.md` no longer call ttmux beta software. Only
  the newest release gets fixes, as before.
- The demo video is also in the repo as an MP4 (`docs/demo.mp4`), with a
  PNG still (`docs/demo-poster.png`), for sites that do not show AVIF.

## 0.10.1 — 2026-10-23

- `cargo install --git https://github.com/statico/ttmux` works again. In
  0.10.0 it failed with "multiple packages with binaries found", because
  the renderer for the demo video was a second binary in the repo. It is
  now a cargo example, which `cargo install` does not count.

## 0.10.0 — 2026-10-22

- Drag a tab along the status bar to reorder the tabs. When you press a
  tab, it is selected and drawn as held (accent-coloured, bold and
  underlined) until you let go. A tab moves only when the pointer would
  still be on it after the move, so tabs of different widths do not swap
  back and forth. While you hold a tab, the panes get no mouse events.
- The README has a new demo video, and the social preview image uses a
  frame from it. `demo/` holds the scripts that make them.

## 0.9.0 — 2026-10-19

Thanks to @benjmin-r and @justinstimatze, whose issues asked for every
change in this release.

- A pane one row high no longer panics when its text wraps, as a client
  started on a 0x0 pty did (#2).
- Moving focus with a direction goes back to the pane it came from when
  that pane is a candidate, as in tmux. `last-pane` (`ctrl+b ;` in the
  tmux preset, or `select-pane -l`) jumps to it (#3).
- Copy mode moves by vi words with `w`, `b` and `e` (#4).
- Scripts can tag panes with tmux's `@` options:
  `set-option -p -t %3 @slot 3`. They show in `list-panes` and in `-F`
  formats as `#{@slot}`, and they survive an upgrade (#5).
- `list-panes` gives each pane's `pid` and `cwd` (`#{pane_pid}`,
  `#{pane_current_path}`) (#6).
- `general.remain-on-exit` keeps a pane on screen after its program
  exits, marked `dead` in `list-panes`, and `respawn-pane [-k] [COMMAND]`
  starts it again in the same tile (#7).
- `split-window -d` and `new-window -d` leave focus where it is (#8).
- A key can run a command when it is pressed, through the `command`
  action, and `select-pane --where @slot=3` finds a pane by its option:
  `"alt+3" = "command select-pane --where @slot=3"` (#9).
- Dependencies are updated.

## 0.8.1 — 2026-10-13

- A client on a slow link no longer freezes on its last frame while its
  keys still reach the panes. Since the tab spinner (0.7.0) a few seconds
  of stall while an agent was busy filled its queue, and the server
  stopped drawing to it for good. Now it skips the frames it missed and
  gets one repaint when it catches up; one the server gives up on is
  disconnected, so it says so.
- `ttmux doctor` waits for the keychain check again; 0.8.0 gave it no time.

## 0.8.0 — 2026-10-12

- Programs can report their own status with OSC 7501. `working`,
  `blocked`, `done` and `error` set the pane's agent mark in place of the
  `[agents]` patterns, and the next shell prompt (OSC 133 `A`) or a reset
  ends them. The pane's border shows the report's progress and message,
  and what a blocked program waits for.
- An agent rings the bell at most once every three seconds, so one that
  flips in and out of needing you cannot flood the terminal.
- The README lists each terminal spec a pane can count on.
- A full reset (`ESC c`) turns off focus events, theme reports, the kitty
  keyboard flags and modifyOtherKeys, and puts back the default cursor.

## 0.7.0 — 2026-10-08

- A tab with a busy agent in it shows a spinner, so it keeps turning in a
  background tab. Claude Code stops animating its own title when it loses
  focus. Pick the style with `agents.busy-spinner`: `braille` (the
  default), `circle`, `line`, `dots` or `none`.

## 0.6.4 — 2026-09-20

- No change to what ttmux does. The code now says why a question from a
  pane must be answered in ttmux, and not passed out to the terminal.

## 0.6.3 — 2026-09-20

- A pane no longer shows `Gi=31;OK` at all. ttmux answers a program's
  kitty graphics question itself. The answer used to come from the outer
  terminal, and the client typed it into the pane as keys.

## 0.6.2 — 2026-09-19

- A pane no longer fills with `Gi=31;OK`. A program's kitty graphics
  question was asked again after every frame, and each answer from the
  terminal arrived as input in the pane that asked.

## 0.6.1 — 2026-09-19

- A pane no longer fills with `Gi=31;OK` for good. When a pane echoed the
  terminal's answer to a kitty graphics query, ttmux sent it back to the
  terminal, which answered again.

## 0.6.0 — 2026-09-18

- Copy mode, as in tmux: select text with the keyboard or a mouse drag,
  and paste it back with the prefix and ]. It is off by default; set
  `general.copy-mode = true`. When it is off, the copy mode key scrolls
  back as before.
- `ttmux upgrade` moves a live session to a new server. The shells stay.
  Use it after you install a new version. On macOS, also use it when the
  terminal that started the session has quit: the keychain and permission
  prompts work again. `ttmux doctor` shows if a session has this problem.
  A session from 0.5 or older cannot move. End it with the old binary.
- `general.update-environment`: new panes get `SSH_AUTH_SOCK` and similar
  variables from the client that attached last. If that client does not
  have one of them, new panes do not get it either.

## 0.5.0 — 2026-09-12

- The config no longer reloads when the file changes. Press the prefix and
  r after editing it. Widget commands in it run as you, so a program that
  writes the file should not get them run unasked; tmux also waits for
  `source-file`.
- Only images are replayed to your terminal: kitty images that would make
  it read a file or shared memory, and iTerm2 sequences other than inline
  files, are dropped.
- `general.clipboard` and `general.notifications` turn off OSC 52 copies
  and desktop notifications from panes. Both stay on by default.
- The tabs in the middle of the status bar stay put when the agent marks
  on the right come and go.
- SECURITY.md compares ttmux with a default tmux.

## 0.4.1 — 2026-09-12

- `ttmux` refuses to attach from inside a pane, as tmux does: into its own
  session it would draw itself inside itself, and for any other session
  `unset TTMUX` forces it. `$TTMUX` in a pane is now the session's socket.
- The tmux keymap sends its prefix with ctrl+b ctrl+b, and the screen
  keymap with ctrl+a a (rename-pane moves to ctrl+a .), for sessions nested
  over ssh.

## 0.4.0 — 2026-09-12

- Programs that ask the terminal where the cursor is, like fzf's ctrl+r,
  get an answer, so they draw at once instead of after the next key.
- Panes get answers to the other queries programs block on: device
  attributes, version, window size, mode reports (DECRQM) and the
  terminal's foreground and background, so neovim, fish and delta pick
  the right theme and stop waiting.
- Synchronized output (mode 2026) holds a pane's redraw until it is
  complete, with a one second limit.
- Focus events reach the focused pane on pane switches and when the
  terminal window gains or loses focus.
- Each pane keeps its own cursor shape, and detaching restores yours.
- OSC 52 copies reach your clipboard, and notifications (OSC 9, 99, 777)
  reach your terminal.
- A paste can no longer end its own bracket early.
- Emoji with skin tones, flags, ZWJ sequences and VS16 take one wide
  cell instead of breaking the line up.
- Scrollback keeps the lines a program scrolls away under a fixed footer,
  as Codex and Claude Code draw, and `CSI 3J` clears it.
- Undercurls and dotted, dashed and double underlines keep their style
  and colour, and blink, hidden and strikethrough are kept too.
- Programs that ask for the kitty keyboard protocol or modifyOtherKeys get
  it, so shift+enter, ctrl+enter and ctrl+i reach them as distinct keys.
- Panes can ask whether the theme is dark or light (`CSI ?996n`, mode
  2031), and XTGETTCAP answers for truecolor, undercurl, cursor shape,
  OSC 52 and synchronized output.
- Colour replies end the way the question did, BEL or ST.
- Video through kitty graphics (`mpv --vo=kitty`) plays instead of printing
  base64: chunked images are replayed whole, a stray escape cancels an
  image the way terminals do, and a big image no longer disconnects you.
- A performance test guards parsing, drawing and redraw size; `make
  bench` prints the numbers.

## 0.3.1 — 2026-09-12

- The settings screen has an About section with the version and the
  project URL.
- Settings and help look cleaner: colour swatches beside hex values, dots
  for switches, spaced leaders, and hints that light up their keys.
- Every text field takes ctrl+y (yank), ctrl+t (transpose), alt+backspace
  and alt+u/l/c on top of the readline keys it already had.
- ctrl+n and ctrl+p move through every list, and ctrl+g cancels an overlay.
- The which-key popup paints its labels on its own background and keeps
  its shadow off the status bar.

## 0.3.0 — 2026-09-12

- Scripting API: `ttmux send-keys`, `split-window`, `select-pane`,
  `list-panes`, `rename-window`, `display-message`, `run ACTION` and more,
  with tmux's names and targets. `ttmux <command> --help` documents one
  command, `ttmux list-commands --json` documents all of them, and the exit
  code says what happened: 0 ran, 1 failed, 2 bad arguments, 3 no session.
  A command with no `-t` acts on the pane the script runs in, as tmux reads
  `$TMUX_PANE`. `split-window`, `new-window` and `break-pane` print the id
  of what they made, and `split-window` and `new-window` take a command to
  run. `-t` names a window by number or by name. `list-panes` and
  `list-windows` take tmux's `-F '#{pane_id}'` format strings. `capture-pane -p` and
  `-S -` work as they do in tmux.
  [API.md](API.md) is the full reference.
- Panes move between tabs: `break-pane` (<kbd>ctrl+t</kbd> <kbd>!</kbd>),
  `join-pane` (<kbd>ctrl+t</kbd> <kbd>@</kbd>), `swap-pane`, and
  `move-tab left`/`right` (<kbd>ctrl+t</kbd> <kbd><</kbd> and <kbd>></kbd>).
- A which-key popup. Hold the prefix and ttmux lists what can follow it.
  Turn it off with `general.which-key = false`.
- A command line on <kbd>ctrl+t</kbd> <kbd>:</kbd>, with Tab completion and
  a usage hint for every scripting command.
- The help overlay scrolls, so a long keymap no longer runs off the bottom.
- SECURITY.md describes the threat model and the hardening.
- The config file is written readable only by you. Widget commands live in
  it and ttmux runs them with `sh -c`.

## 0.2.0 — 2026-09-11

- Custom status widgets: a widget runs a shell command on an interval and
  shows what it prints.
- Config hot reloading. ttmux watches the file and reloads it when you save.
- A divider border style: one shared line between panes, like tmux.
- Pick a colour by dragging across the grid in the settings screen.
- `rename-pane` names a pane. A name you set is never replaced by a title
  the program sets, and a program's title names the pane, not the tab,
  unless the tab holds one pane.
- Every text field takes the readline keys: ctrl+a, ctrl+e, ctrl+w, ctrl+k,
  ctrl+u, alt+b, alt+f, and the rest.
- Keystroke latency in a busy pane is down from 9.6ms to 1.9ms.
- Panes are told the terminal takes 24-bit colour, so a program no longer
  falls back to the 16 ANSI colours.

## 0.1.0 — 2026-09-11

The first release. Beta software.

- Tiling panes and free-floating panes, with drag and drop in both modes.
- Mouse support: click to focus, drag a divider or a corner to resize, and
  wheel to scroll.
- A settings screen and a command palette inside the app. The config file is
  TOML at `~/.config/ttmux/ttmux.toml`.
- Border styles: curved, square, heavy, double, dashed, and none.
- A client and server split, so a session survives a detach and an upgrade.
- Status bar widgets in a header, a footer, or both.
- Coding-agent marks per pane, and a key that goes to the next pane that
  wants you.
- Inline images pass through for the kitty, iTerm2, and sixel protocols.
- Three keybinding presets: vim, tmux, and screen.
- A Homebrew formula: `brew install statico/tap/ttmux`.
- macOS on Apple silicon and Intel, and Linux on x86_64 and aarch64.
