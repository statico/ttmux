//! What ttmux's vt100 fork does that upstream did not. See vendor/vt100/TTMUX.md.

use vt100::{Color, Parser, UnderlineStyle};

fn screen(bytes: &str) -> Parser {
    let mut p = Parser::new(5, 20, 100);
    p.process(bytes.as_bytes());
    p
}

#[test]
fn the_line_drawing_character_set_draws_lines() {
    // The top and side of a box, as ncurses sends them for xterm-256color.
    let p = screen("\x1b(0lqqk\x1b(B lqqk\r\n\x1b(0x\x1b(B~x\x1b(0~");
    assert_eq!(p.screen().contents(), "┌──┐ lqqk\n│~x·");
    // As a VT100 has it: the set waits in G1, and SO and SI switch to it.
    let p = screen("\x1b)0q\x0eq\x0fq");
    assert_eq!(p.screen().contents(), "q─q");
    // The set is saved with the cursor, and a full reset ends it.
    let p = screen("\x1b(0\x1b7\x1b(Bq\x1b8\x1b[Cq");
    assert_eq!(p.screen().contents(), "q─");
    assert_eq!(screen("\x1b(0\x1bcq").screen().contents(), "q");
}

#[test]
fn emoji_clusters_take_one_wide_cell() {
    for (text, cluster) in [
        ("a\u{26a0}\u{fe0f}b", "\u{26a0}\u{fe0f}"),
        ("a👩\u{200d}💻b", "👩\u{200d}💻"),
        ("a👍🏽b", "👍🏽"),
        ("a🇺🇸b", "🇺🇸"),
        (
            "a👨\u{200d}👩\u{200d}👧\u{200d}👦b",
            "👨\u{200d}👩\u{200d}👧\u{200d}👦",
        ),
    ] {
        let p = screen(text);
        let s = p.screen();
        assert_eq!(s.cell(0, 1).unwrap().contents(), cluster, "{text:?}");
        assert!(s.cell(0, 1).unwrap().is_wide(), "{text:?}");
        assert!(s.cell(0, 2).unwrap().is_wide_continuation(), "{text:?}");
        assert_eq!(s.cell(0, 3).unwrap().contents(), "b", "{text:?}");
        assert_eq!(s.cursor_position(), (0, 4), "{text:?}");
    }
    // Two flags are two clusters, not one four-wide blob.
    let p = screen("🇺🇸🇫🇷");
    assert_eq!(p.screen().cell(0, 2).unwrap().contents(), "🇫🇷");
}

#[test]
fn a_wide_character_with_one_column_left_wraps_the_row() {
    // 1 + 9 * 2 columns, then one that is too narrow for the next.
    let text = "a一二三四五六七八九十一";
    let p = screen(text);
    assert!(p.screen().row_wrapped(0));
    assert_eq!(p.screen().contents(), text);
    // A new server draws the screen of the old one again, here with a blank
    // line inserted after the row.
    let mut old = screen(text);
    old.process(b"\x1b[L");
    let new = screen(&String::from_utf8(old.screen().state_formatted()).unwrap());
    assert_eq!(new.screen().cell(0, 19).unwrap().contents(), "");
    assert_eq!(new.screen().cell(2, 0).unwrap().contents(), "十");
}

#[test]
fn a_region_pinned_to_the_top_still_feeds_scrollback() {
    // Codex's shape: a footer held in row 5, history scrolling above it.
    let mut p = screen("\x1b[1;4r\x1b[4;1H");
    for i in 0..10 {
        p.process(format!("line{i}\r\n").as_bytes());
    }
    p.screen_mut().set_scrollback(100);
    // Ten newlines at the region's bottom: three blank rows, then line0-6.
    assert_eq!(p.screen().scrollback(), 10);
    // A region lower down scrolls in place, as it always did.
    let mut p = screen("\x1b[2;4r\x1b[4;1H");
    for i in 0..10 {
        p.process(format!("line{i}\r\n").as_bytes());
    }
    p.screen_mut().set_scrollback(100);
    assert_eq!(p.screen().scrollback(), 0);
}

#[test]
fn a_byte_that_is_not_utf_8_keeps_its_column() {
    // A Latin-1 file: `café au lait`.
    let mut p = Parser::new(5, 20, 100);
    p.process(b"caf\xe9 au lait|\r\n");
    p.process("caf\u{fffd} au lait|".as_bytes());
    assert_eq!(
        p.screen().contents(),
        "caf\u{fffd} au lait|\ncaf\u{fffd} au lait|"
    );
}

#[test]
fn a_shorter_screen_keeps_the_newest_lines_and_the_cursor() {
    // A full shell pane, split in two: the prompt is what must stay in view,
    // and what no longer fits is history, not gone.
    let text: String = (1..=9).map(|i| format!("line{i}\r\n")).collect();
    let mut p = Parser::new(10, 20, 100);
    p.process(format!("{text}prompt$").as_bytes());
    p.screen_mut().set_size(5, 20);
    assert_eq!(p.screen().contents(), "line6\nline7\nline8\nline9\nprompt$");
    assert_eq!(p.screen().cursor_position(), (4, 7));
    assert_eq!(p.screen().scrolled_off(), 5);
    assert_eq!(
        p.screen().history(),
        ["line1", "line2", "line3", "line4", "line5"]
    );
    // Blank rows under the cursor go first, so a short one does not move.
    let mut p = Parser::new(10, 20, 100);
    p.process(b"line1\r\nprompt$");
    p.screen_mut().set_size(5, 20);
    assert_eq!(p.screen().contents(), "line1\nprompt$");
    assert_eq!(p.screen().scrolled_off(), 0);
    // The shell's screen under a full-screen program shrinks the same way.
    let mut p = Parser::new(10, 20, 100);
    p.process(format!("{text}prompt$\x1b[?1049h\x1b[10;1Hstatus").as_bytes());
    p.screen_mut().set_size(5, 20);
    p.process(b"\x1b[?1049l");
    assert_eq!(p.screen().contents(), "line6\nline7\nline8\nline9\nprompt$");
    assert_eq!(p.screen().cursor_position(), (4, 7));
}

#[test]
fn tab_stops_can_be_set_and_cleared() {
    // What `tabs -4` sends, on a screen of 20 columns.
    let mut p = screen("\r\x1b[3g\x1bH    \x1bH    \x1bH    \x1bH    \x1bH\r");
    p.process(b"\ta\tb\t\tc");
    assert_eq!(p.screen().contents(), "    a   b       c");
    // Back by one stop, by two, and on by two.
    p.process(b"\x1b[2K\x1b[1;11H\x1b[ZB\x1b[2ZA\x1b[2IC");
    assert_eq!(p.screen().contents(), "    A   B   C");
    // Clear the stop at column 4.
    p.process(b"\x1b[2K\x1b[1;5H\x1b[g\r\ta");
    assert_eq!(p.screen().contents(), "        a");
    // The columns of a wider screen have stops too, and a reset brings back
    // the first ones.
    p.screen_mut().set_size(5, 40);
    p.process(b"\x1b[1;22H\tb");
    assert_eq!(p.screen().cell(0, 24).unwrap().contents(), "b");
    p.process(b"\x1bc\ta");
    assert_eq!(p.screen().contents(), "        a");
}

#[test]
fn a_new_height_leaves_long_lines_as_they_were() {
    // A line that filled its row and has not wrapped yet.
    for rows in [3, 6] {
        let mut p = Parser::new(4, 5, 10);
        p.process(b"abcde\x1b7");
        p.screen_mut().set_size(rows, 5);
        p.process(b"f");
        assert_eq!(p.screen().contents(), "abcdef", "{rows} rows");
        // The saved cursor waits to wrap, too.
        p.process(b"\x1b8g");
        assert_eq!(p.screen().contents(), "abcdeg", "{rows} rows");
    }
    // One that has wrapped is still one line.
    let mut p = Parser::new(4, 5, 10);
    p.process(b"abcdefg");
    p.screen_mut().set_size(3, 5);
    assert_eq!(p.screen().contents(), "abcdefg");
}

#[test]
fn what_an_edit_uncovers_has_the_background_colour() {
    // vim with a coloured background scrolls with these and does not draw
    // the blank lines again.
    for (edit, row, col) in [
        ("\x1b[H\x1b[L", 0, 0),
        ("\x1b[H\x1b[M", 4, 0),
        ("\x1b[S", 4, 0),
        ("\x1b[T", 0, 0),
        ("\x1b[H\x1bM", 0, 0),
        ("\x1b[5H\n", 4, 0),
        ("\x1b[5;20Hab", 4, 1),
        ("\x1b[H\x1b[@", 0, 0),
        ("\x1b[H\x1b[P", 0, 19),
    ] {
        // Underlined too: a blank cell takes the colour only.
        let p = screen(&format!("1\r\n2\r\n3\r\n4\r\n5\x1b[4;44m{edit}"));
        let cell = p.screen().cell(row, col).unwrap();
        assert_eq!(cell.contents(), "", "{edit:?}");
        assert_eq!(cell.bgcolor(), Color::Idx(4), "{edit:?}");
        assert!(!cell.underline(), "{edit:?}");
    }
}

#[test]
fn csi_3j_clears_the_scrollback_only() {
    let mut p = screen("");
    for i in 0..10 {
        p.process(format!("line{i}\r\n").as_bytes());
    }
    p.process(b"\x1b[3J");
    p.screen_mut().set_scrollback(100);
    assert_eq!(p.screen().scrollback(), 0);
    assert!(p.screen().contents().contains("line9"));
}

#[test]
fn line_moves_outside_the_scroll_region_do_nothing() {
    // Rows 2 and 3 scroll; the header above and the footer below do not.
    for (row, seq) in [
        (1, "\x1b[L"),
        (1, "\x1b[M"),
        (1, "\x1bM"),
        (4, "\x1b[L"),
        (4, "\x1b[M"),
        (5, "\x1b[2M"),
    ] {
        let p = screen(&format!("1\r\n2\r\n3\r\n4\r\n5\x1b[2;3r\x1b[{row};1H{seq}"));
        assert_eq!(
            p.screen().contents(),
            "1\n2\n3\n4\n5",
            "{seq:?} in row {row}"
        );
    }
}

#[test]
fn setting_a_scroll_region_homes_the_cursor() {
    let mut p = screen("\x1b[2;4rtop");
    assert_eq!(p.screen().contents(), "top");
    // In origin mode, home is the first row of the region.
    p.process(b"\x1b[?6h\x1b[2;4rhere");
    assert_eq!(p.screen().contents(), "top\nhere");
}

#[test]

fn rep_repeats_the_last_character() {
    // How ncurses draws a run of one character where terminfo has `rep`.
    let p = screen("[-\x1b[9b]");
    assert_eq!(p.screen().contents(), "[----------]");
    let p = screen("\x1b(0q\x1b[3b\x1b(B|");
    assert_eq!(p.screen().contents(), "────|");
    // Nothing to repeat, and more than any screen holds.
    assert_eq!(screen("\x1b[5b").screen().contents(), "");
    let p = screen("x\x1b[65535b");
    assert!(p.screen().contents().starts_with("xxx"));
}

#[test]
fn extended_sgr_is_kept_on_the_cell() {
    let p =
        screen("\x1b[4:3;58:2::255:0:0;9;5;8mA\x1b[4:0;59;29;25;28;21mB\x1b[38:2::1:2:3;48;5;7mC");
    let s = p.screen();
    let a = s.cell(0, 0).unwrap();
    assert_eq!(a.underline_style(), UnderlineStyle::Curly);
    assert_eq!(a.underline_color(), Color::Rgb(255, 0, 0));
    assert!(a.strikethrough() && a.blink() && a.hidden());
    let b = s.cell(0, 1).unwrap();
    assert_eq!(b.underline_style(), UnderlineStyle::Double);
    assert_eq!(b.underline_color(), Color::Default);
    assert!(!b.strikethrough() && !b.blink() && !b.hidden());
    let c = s.cell(0, 2).unwrap();
    assert_eq!(c.fgcolor(), Color::Rgb(1, 2, 3));
    assert_eq!(c.bgcolor(), Color::Idx(7));
    // The semicolon spelling of an underline colour eats its arguments:
    // upstream read the `2` as dim.
    let p = screen("\x1b[58;2;1;2;3mD");
    let d = p.screen().cell(0, 0).unwrap();
    assert!(!d.dim());
    assert_eq!(d.underline_color(), Color::Rgb(1, 2, 3));
}

#[test]
fn a_huge_count_does_no_more_than_fill_the_screen() {
    // Every pane waits while one of these is worked out.
    let start = std::time::Instant::now();
    for seq in ["\x1b[65535@", "\x1b[65535L", "\x1b[65535T"] {
        let mut p = Parser::new(50, 200, 100);
        p.process(b"text\r");
        p.process(seq.repeat(5).as_bytes());
        assert_eq!(p.screen().contents(), "", "{seq:?}");
    }
    assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
    // Scrolling a region away leaves its own lines in history, no blank ones.
    let mut p = screen("1\r\n2\r\n3\r\n4\r\n5\x1b[1;2r\x1b[99S");
    assert_eq!(p.screen().history(), ["1", "2"]);
    p.process(b"\x1b[r");
    assert_eq!(p.screen().contents(), "\n\n3\n4\n5");
}

#[test]
fn text_stays_on_its_row_while_autowrap_is_off() {
    // fastfetch turns it off so that a long line does not break its logo.
    let long = "abcdefghijklmnopqrstuvwxyz";
    let mut p = screen(&format!("\x1b[?7l{long}\r\n{long}"));
    assert_eq!(
        p.screen().contents(),
        "abcdefghijklmnopqrsz\nabcdefghijklmnopqrsz"
    );
    assert_eq!(p.screen().cursor_position(), (1, 19));
    // The cursor is on the last column, not past it: erase takes that too.
    p.process(b"\x1b[K");
    assert!(p.screen().contents().ends_with("\nabcdefghijklmnopqrs"));
    // A wide character does not fit in the one column that is left.
    p.process("\x1b[H\x1b[2J\x1b[1;20H界".as_bytes());
    assert_eq!(p.screen().contents(), "");
    p.process(b"\x1b[H\x1b[?7h");
    p.process(long.as_bytes());
    assert_eq!(p.screen().contents(), long);
}

#[test]
fn text_wraps_on_tiny_screens() {
    // A one-row pane: wrapping scrolls the row just written away. Issue #2.
    let mut p = Parser::new(1, 5, 10);
    p.process(b"abcdefghij\r\nkl");
    assert_eq!(p.screen().contents(), "kl");
    // A wide character on a one-column screen.
    let mut p = Parser::new(3, 1, 10);
    p.process("a界b界".as_bytes());
    p.process(b"\x1b[1;1r\x1b[1;1Habc");
}

#[test]
fn csi_s_and_u_save_and_restore_the_cursor() {
    // A prompt that puts a clock in the corner and comes back.
    let p = screen("$ ls\x1b[s\x1b[1;16H12:00\x1b[u -l");
    assert_eq!(p.screen().contents(), "$ ls -l        12:00");
}

#[test]
fn narrowing_through_a_wide_character_leaves_no_half_of_it() {
    // What a shell does on SIGWINCH: back to the margin, then erase or redraw.
    for redraw in ["\r\x1b[K", "\rabcd", "\r\x1b[P", "\x1b[1;3H\x1b[X"] {
        let mut p = Parser::new(3, 4, 10);
        p.process("ab界".as_bytes());
        p.screen_mut().set_size(3, 3);
        assert!(!p.screen().cell(0, 2).unwrap().is_wide(), "{redraw:?}");
        p.process(redraw.as_bytes());
    }
}

#[test]
fn an_emoji_that_grows_wide_at_the_margin_goes_to_the_next_row() {
    for emoji in ["\u{26a0}\u{fe0f}", "🇺🇸"] {
        let p = screen(&format!("{}{emoji}b", "-".repeat(19)));
        let s = p.screen();
        assert_eq!(s.cell(0, 19).unwrap().contents(), "", "{emoji}");
        assert!(s.row_wrapped(0), "{emoji}");
        assert_eq!(s.cell(1, 0).unwrap().contents(), emoji);
        assert!(s.cell(1, 0).unwrap().is_wide(), "{emoji}");
        assert_eq!(s.cell(1, 2).unwrap().contents(), "b", "{emoji}");
        // Without autowrap there is no next row to go to.
        let p = screen(&format!("\x1b[?7l{}{emoji}", "-".repeat(19)));
        let s = p.screen();
        assert_eq!(s.cell(0, 19).unwrap().contents().chars().count(), 1);
        assert_eq!(s.cursor_position().0, 0, "{emoji}");
    }
}

#[test]
fn inserting_in_the_middle_of_a_wide_character_erases_it() {
    let p = screen("a界b\x1b[1;3H\x1b[2@");
    let s = p.screen();
    assert!(!s.cell(0, 1).unwrap().is_wide());
    assert!((0..20).all(|c| !s.cell(0, c).unwrap().is_wide_continuation()));
    assert_eq!(s.contents(), "a    b");
}

#[test]
fn history_joins_a_wrapped_line() {
    // A new server prints these again, and the line must wrap again.
    let p = screen("abcdefghijklmnopqrstuvwxyz\r\n1\r\n2\r\n3\r\n4\r\n5");
    assert_eq!(p.screen().history(), ["abcdefghijklmnopqrstuvwxyz"]);
}

/// A new server draws the screen of the old one again. Whatever the programs
/// did to that screen, the two must be the same.
#[test]
fn a_random_screen_drawn_again_is_the_same() {
    const SIZE: (u16, u16) = (4, 6);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut pick = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) % n
    };
    for _ in 0..30_000 {
        let mut text = String::new();
        for _ in 0..3 + pick(30) {
            let n = 1 + pick(7);
            text += &match pick(20) {
                0..=6 => [
                    "a",
                    "bc",
                    "defghi",
                    "界",
                    "x界",
                    "e\u{301}",
                    "\u{26a0}\u{fe0f}",
                    " ",
                ][pick(8) as usize]
                    .to_string(),
                7 => "\r\n".into(),
                8 => ["\n", "\r", "\x08", "\t", "\x1bM", "\x1b7", "\x1b8"][pick(7) as usize].into(),
                9 | 10 => format!("\x1b[{};{n}H", 1 + pick(4)),
                11 | 12 => format!("\x1b[{}m", [0, 1, 4, 7, 41, 42, 31, 49][pick(8) as usize]),
                13 => format!("\x1b[{}{}", pick(3), ["J", "K"][pick(2) as usize]),
                14 => format!("\x1b[{};4r", 1 + pick(3)),
                15 => format!("\x1b[?7{}", ["l", "h"][pick(2) as usize]),
                _ => format!("\x1b[{n}{}", b"LM@PXSTABCD"[pick(11) as usize] as char),
            };
        }
        let mut old = Parser::new(SIZE.0, SIZE.1, 10);
        old.process(text.as_bytes());
        let mut new = Parser::new(SIZE.0, SIZE.1, 10);
        new.process(&old.screen().state_formatted());
        let (old, new) = (old.screen(), new.screen());
        assert_eq!(old.cursor_position(), new.cursor_position(), "{text:?}");
        for row in 0..SIZE.0 {
            assert_eq!(old.row_wrapped(row), new.row_wrapped(row), "{text:?}");
            for col in 0..SIZE.1 {
                let (a, b) = (old.cell(row, col), new.cell(row, col));
                assert_eq!(a, b, "{row},{col} of {text:?}");
            }
        }
    }
}

/// Everything in `p`, history first, one string for each unwrapped line.
fn lines(p: &Parser) -> Vec<String> {
    let mut s = p.screen().clone();
    s.set_scrollback(usize::MAX);
    let mut text = String::new();
    for back in (0..=s.scrollback()).rev() {
        s.set_scrollback(back);
        let rows = if back > 0 { 1 } else { s.size().0 };
        for row in 0..rows {
            text += &s.rows(0, s.size().1).nth(row.into()).unwrap();
            text += if s.row_wrapped(row) { "" } else { "\n" };
        }
    }
    text.trim_matches('\n').lines().map(Into::into).collect()
}

#[test]
fn a_new_width_rewraps_long_lines_in_the_history_and_on_the_screen() {
    let long = "The quick brown fox jumps over the lazy dog";
    let text = [long, "1", "2", "3", long, "$ "];
    let mut p = screen(&text.join("\r\n"));
    for cols in [12, 7, 43, 60, 1, 20] {
        p.screen_mut().set_size(5, cols);
        if cols > 2 {
            assert_eq!(lines(&p), text, "{cols} columns");
            assert_eq!(p.screen().cursor_position(), (4, 2), "{cols} columns");
        }
    }
    let rows: Vec<String> = p.screen().rows(0, 20).collect();
    let end = ["The quick brown fox ", "jumps over the lazy ", "dog", "$ "];
    assert_eq!(rows[1..], end);
}

#[test]
fn a_narrower_screen_uses_its_blank_rows_before_it_scrolls() {
    let mut p = screen("abcdefghijklmnopqrst\r\n$ ");
    p.screen_mut().set_size(5, 8);
    assert_eq!(p.screen().contents(), "abcdefghijklmnopqrst\n$ ");
    assert_eq!(p.screen().cursor_position(), (3, 2));
    assert_eq!(p.screen().scrolled_off(), 0);
    // And a cleared screen does not get its history back.
    let mut p = screen("1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[H\x1b[Jabcdefghijklmnopqrst\r\n$ ");
    for cols in [8, 20] {
        p.screen_mut().set_size(5, cols);
        assert_eq!(p.screen().contents(), "abcdefghijklmnopqrst\n$ ");
        assert_eq!(p.screen().history(), ["1"]);
    }
}

#[test]
fn a_rewrap_moves_wide_characters_whole() {
    let text = "a一二三四五六七八九十";
    let mut p = screen(text);
    for cols in [6, 7, 2, 3, 20, 1] {
        p.screen_mut().set_size(12, cols);
        for (row, col) in (0..12).flat_map(|r| (0..cols).map(move |c| (r, c))) {
            if p.screen().cell(row, col).unwrap().is_wide() {
                let next = p.screen().cell(row, col + 1).unwrap();
                assert!(next.is_wide_continuation(), "{cols} columns");
            }
        }
        // One column has no room for them at all.
        let text = if cols == 1 { "a" } else { text };
        assert_eq!(p.screen().contents(), text, "{cols} columns");
    }
}

#[test]
fn the_cursor_keeps_its_place_in_a_rewrapped_line() {
    // Typing goes on where it was: after the text, in it, at the margin.
    for (text, typed) in [
        ("abcdefghijklmnop", "abcdefghijklmnop!"),
        ("abcdefghijklmnop\x1b[1;11H", "abcdefghij!lmnop"),
        ("abcdefghijklmnopqrst", "abcdefghijklmnopqrst!"),
        ("abcdefghijklmnopqrstuvwxyz", "abcdefghijklmnopqrstuvwxyz!"),
    ] {
        for cols in [4, 5, 8, 10, 16, 26, 40] {
            let mut p = screen(text);
            p.screen_mut().set_size(9, cols);
            p.process(b"!");
            assert_eq!(p.screen().contents(), typed, "{cols} columns");
        }
    }
    // Where there is no text, it stays on its row and on the screen.
    let mut p = screen("a\r\n\x1b[18Cb\x1b[1;15H");
    p.screen_mut().set_size(5, 10);
    assert_eq!(p.screen().cursor_position(), (0, 9));
}

#[test]
fn a_rewrap_keeps_the_blanks_in_a_line() {
    // The margin comes in the blanks, which are cells with no text.
    let mut p = screen("\x1b[10Ca");
    for cols in [4, 5, 11, 20] {
        p.screen_mut().set_size(5, cols);
        assert_eq!(p.screen().contents(), "          a", "{cols} columns");
    }
}

#[test]
fn a_saved_cursor_below_the_text_stays_on_a_narrower_screen() {
    let mut p = screen("\x1b[4;20H\x1b7\x1b[H");
    p.screen_mut().set_size(5, 10);
    p.process(b"\x1b8\x1b[2@");
    assert_eq!(p.screen().cursor_position(), (3, 9));
}

#[test]
fn a_new_width_cuts_the_alternate_screen() {
    // A full-screen program draws it all again.
    let mut p = screen("abcdefghijklmnop\r\n\x1b[?1049habcdefghijklmnop");
    p.screen_mut().set_size(5, 10);
    assert_eq!(p.screen().contents(), "abcdefghij");
    p.process(b"\x1b[?1049l");
    assert_eq!(p.screen().contents(), "abcdefghijklmnop");
}

#[test]
fn a_prompt_that_the_shell_draws_again_is_cut() {
    // The shell goes up as many rows as it drew, whatever they hold now.
    let mut p = screen("abcdefghijklmnop\r\n------------------\r\n$ abc       12:00");
    p.screen_mut().resize(5, 10, Some(1), &mut []);
    let rows: Vec<String> = p.screen().rows(0, 10).collect();
    assert_eq!(
        rows,
        ["abcdefghij", "klmnop", "----------", "$ abc     ", ""]
    );
    assert_eq!(p.screen().cursor_position(), (3, 9));
}

#[test]
fn a_position_in_the_text_follows_it_through_a_rewrap() {
    let mut p = screen("abcdefghijklmnop\r\n1\r\n2\r\n3\r\n4\r\nABCDEFGHIJKLMNOP");
    assert_eq!(p.screen().scrolled_off(), 1);
    let mut at = [(0, 12), (2, 0), (5, 5)];
    p.screen_mut().resize(5, 10, None, &mut at);
    assert_eq!(at, [(1, 2), (3, 0), (6, 5)]);
    assert_eq!(p.screen().scrolled_off(), 3);
    p.screen_mut().resize(5, 20, None, &mut at);
    assert_eq!(at, [(0, 12), (2, 0), (5, 5)]);
    assert_eq!(p.screen().scrolled_off(), 1);
}

#[test]
fn random_text_survives_random_widths() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut pick = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) % n
    };
    for _ in 0..5_000 {
        let text: String = (0..pick(60))
            .map(|_| ["a", "bcd", "界", "x界", "\u{26a0}\u{fe0f}", " ", "\r\n"][pick(7) as usize])
            .collect();
        let mut p = Parser::new(4, 6, 1000);
        p.process(text.as_bytes());
        let was = lines(&p);
        for _ in 0..4 {
            let cols = 2 + pick(12) as u16;
            p.screen_mut().set_size(4, cols);
            assert_eq!(lines(&p), was, "{cols} columns: {text:?}");
        }
    }
}

#[test]
fn a_rewrap_keeps_to_the_length_of_the_history() {
    let mut p = Parser::new(2, 20, 4);
    p.process("abcdefghijklmnopqrst\r\n".repeat(9).as_bytes());
    p.screen_mut().set_size(2, 5);
    p.screen_mut().set_scrollback(usize::MAX);
    assert_eq!(p.screen().scrollback(), 4);
}
