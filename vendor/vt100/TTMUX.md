# ttmux's vt100

vt100 0.16.2 (https://github.com/doy/vt100-rust, MIT), vendored so ttmux
can fix what its panes run into. Changes from upstream:

- Emoji clusters take the cells a modern terminal gives them: VS16
  (`⚠️`), ZWJ sequences, skin tones and flag pairs share one wide cell.
- The line drawing character set (`ESC ( 0`, `ESC ) 0` with SO and SI) draws
  lines, not the letters `lqqk`.
- Lines scrolled off a region anchored at the top row go to scrollback,
  as in xterm, so apps that pin a footer with DECSTBM keep their history.
- `CSI L`, `CSI M` and `ESC M` scroll nothing while the cursor is outside
  the scroll region, as in xterm.
- `CSI r` moves the cursor to the first row of the screen, and to that of the
  region only in origin mode, as in xterm.
- A byte that is not UTF-8, and U+FFFD itself, shows as `�`, one column wide.
  Before, it took no place and the rest of the line moved left.
- `CSI 3 J` clears the scrollback.
- `CSI @`, `L`, `S` and `T` stop at the size of the line or scroll region,
  so a huge count takes no time and `S` adds no blank rows to the scrollback.
- Lines and cells that a scroll, an insert or a delete brings in take the
  current background colour, as `bce` in the xterm-256color terminfo says.
- `Screen::scrolled_off` counts the rows that have left the top of the
  screen, so copy mode can hold a selection on its text.
- A screen made shorter keeps the cursor's row and the text above it: what
  does not fit goes to scrollback, where the newest rows used to be cut off.
- A resize that changes only the height leaves wrapped lines, and a line
  waiting to wrap, as they were.
- `CSI n b` (REP) repeats the last character. ncurses draws a run of one
  character with it.
- SGR: underline styles (`4:0`–`4:5`, `21`), underline colour (`58`/`59`),
  strikethrough, blink, hidden, and colon-form colours (`38:2::r:g:b`).
  An unknown `58;…` no longer leaks its arguments as other attributes.
- `CSI f` (HVP) moves the cursor like `CSI H`.
- `Screen::cursor_position` is the last column, not the one after it, while
  the cursor waits to wrap.
- `CSI ? 7 l` (DECAWM) keeps text on its row, and `Screen::autowrap` reports
  it. `Callbacks::unhandled_csi` is told of it too, for where it happened.
- A window title or icon name may contain `;`.
- `Callbacks::unhandled_dcs` hands over DCS strings, for XTGETTCAP.
- `CSI s` and `CSI u` save and restore the cursor, like `ESC 7` and `ESC 8`.
- `Callbacks::reset` is called after a full reset (RIS).
- `Callbacks::unhandled_osc` is told whether the OSC ended with BEL, so a
  reply can end the same way.
- An OSC over 16 MB is dropped, not collected for ever.
- Tab stops: `ESC H` sets one, `CSI g` clears it and `CSI 3 g` all of them, as
  the `tabs` command does. `CSI I` and `CSI Z` move forward and back by them.
- Text that wraps on a one-row screen, or a wide character on a
  one-column screen, no longer underflows and panics.
- A row is marked as wrapped also when a wide character went to the next row
  because one column was left, so a copy of the text joins the two.
- Narrowing the screen through the middle of a wide character clears it,
  rather than leave half of one for a later edit to panic on.
- An emoji that grows wide in the last column (`⚠` and VS16, a flag) goes to
  the next row, as a character that is wide from the start does.
- `CSI @` in the middle of a wide character erases it. Its halves came apart.
- `Screen::state_formatted` draws a row that wrapped for a wide character so
  that it wraps again, and `Screen::history` joins the rows of a wrapped line.
- A new width wraps the long lines of the primary screen and the scrollback
  again, where it used to cut them. The alternate screen is still cut.
  `Screen::resize` also leaves out a prompt that the shell will draw again, and
  moves positions with the text they are on.
